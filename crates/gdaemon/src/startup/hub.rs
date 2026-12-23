//! The no-worker form's hub step: connect with Python's retry delays, apply the schema and
//! verify it, and the schema identity checks `gdaemon schema verify` shares with it.
//!
//! A verify refusal is a [`VerifyRefusal`], matched by type. Its public text is fixed, and its
//! detail, which names versions and drift, belongs in the daemon log only.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use deadpool_postgres::tokio_postgres::error::SqlState;
use gobby_core::bootstrap::{
    bootstrap_path, postgres_database_url_from_bootstrap_file, read_files_home_view_at,
};
use gobby_core::hub_identity::{
    IdentityError, IdentityNotice, NoticeLevel, ensure_personal_project, ensure_system_session,
    require_sole_user, upsert_machine_seen,
};
use gobby_core::local_api_key::{AdoptionError, AdoptionOutcome, adopt_local_api_key};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres::{
    InvalidDatabaseUrl, TlsConnectorUnavailable, connect_readwrite_without_grant,
};
use gobby_core::schema::{SchemaError, SchemaIdentityContract, SchemaRunner, VerificationReport};
use uuid::Uuid;

use crate::startup::progress::StartupProgress;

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

    /// The text a pre-auth body may carry: [`VERIFY_REFUSED`], whatever the detail.
    pub fn public_reason(&self) -> &'static str {
        VERIFY_REFUSED
    }
}

impl std::fmt::Display for VerifyRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.public_reason())
    }
}

impl std::error::Error for VerifyRefusal {}

/// How one failed attempt ends the hub step.
#[derive(Debug)]
pub enum ConnectError {
    /// The hub is unavailable for now; the next delay applies.
    Transient(String),
    /// The login can never succeed on retry: PostgreSQL refused it with a SQLSTATE that is not
    /// unavailability (wrong credentials, a missing database, a role at its connection limit),
    /// the database URL does not parse, or the TLS connector cannot be built. It carries
    /// psycopg's class name for the error.
    Admission(String),
    /// Verify refused the schema; its detail was logged where it was built.
    Refused(VerifyRefusal),
    /// Any other failure: the start exits nonzero.
    Exit(anyhow::Error),
}

/// What the hub step ends with; `R` is the connect loop's [`VerifyRefusal`] or a [`HubRefusal`].
#[derive(Debug)]
pub enum HubOutcome<T, R = VerifyRefusal> {
    Ready(T),
    Refused(R),
    Exit(anyhow::Error),
}

/// A sticky refusal of the whole hub step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubRefusal {
    Verify(VerifyRefusal),
    NoSoleUser { found: i64 },
}

impl HubRefusal {
    /// The text a pre-auth body may carry: fixed, with at most a user count.
    pub fn public_reason(&self) -> String {
        match self {
            Self::Verify(refusal) => refusal.public_reason().to_owned(),
            Self::NoSoleUser { found } => IdentityError::NoSoleUser(*found).to_string(),
        }
    }
}

/// How one identity step's result ends the hub step: a hub without exactly one user is a sticky
/// refusal, and every other identity error, an ownership conflict included, exits with its text,
/// a driver error as [`render_error`] renders it.
pub fn identity_outcome<T>(result: Result<T, IdentityError>) -> HubOutcome<T, HubRefusal> {
    match result {
        Ok(value) => HubOutcome::Ready(value),
        Err(IdentityError::NoSoleUser(found)) => {
            HubOutcome::Refused(HubRefusal::NoSoleUser { found })
        }
        Err(error) => HubOutcome::Exit(DriverFailure::redact(error.into())),
    }
}

/// The text a start exits with when the runtime role cannot be taken; the driver error is
/// logged.
pub const ROLE_UNAVAILABLE: &str = "PostgreSQL runtime role is unavailable";

/// The no-worker form's hub step: connect, apply and verify, take the runtime role, then write
/// this machine's identity as that role. It is recorded on `progress` once it completes.
pub async fn run_hub_step<C: HubConnector<Client = postgres::Client>>(
    connector: Arc<C>,
    home: &Path,
    bootstrap_path: &Path,
    runtime_role: &'static str,
    progress: &StartupProgress,
) -> HubOutcome<(), HubRefusal> {
    let client = match connect_with_retry(connector, &STARTUP_RETRY_DELAYS).await {
        HubOutcome::Ready(client) => client,
        HubOutcome::Refused(refusal) => return HubOutcome::Refused(HubRefusal::Verify(refusal)),
        HubOutcome::Exit(error) => return HubOutcome::Exit(error),
    };
    let (home, bootstrap_path) = (home.to_owned(), bootstrap_path.to_owned());
    // The client is used and dropped on the blocking pool.
    let identity = tokio::task::spawn_blocking(move || {
        let mut client = client;
        match identity_steps(&mut client, &home, &bootstrap_path, runtime_role) {
            Ok(()) => HubOutcome::Ready(()),
            Err(stop) => stop,
        }
    })
    .await;
    let outcome = identity
        .unwrap_or_else(|error| HubOutcome::Exit(anyhow!("hub identity step failed: {error}")));
    if matches!(outcome, HubOutcome::Ready(())) {
        progress.record_hub_step();
    }
    outcome
}

/// The runtime role, then `_personal`, the sole user, this machine's row, the local API key and
/// the system session, in that order. A key adoption failure or legacy-config skip is warned once,
/// a failed readback that leaves a minted key live is warned once before the failure, and the
/// start continues. The identity steps' own lines are logged here at their levels, the marker's
/// before its step's result is acted on, so a failed publish still leaves them.
fn identity_steps(
    client: &mut postgres::Client,
    home: &Path,
    bootstrap_path: &Path,
    runtime_role: &str,
) -> Result<(), HubOutcome<(), HubRefusal>> {
    let exit = |error: anyhow::Error| HubOutcome::Exit(error);
    take_runtime_role(client, runtime_role).map_err(|error| {
        tracing::error!(
            target: "gobby.lifecycle",
            "PostgreSQL runtime role {runtime_role} could not be taken: {}",
            render_error(&error)
        );
        exit(anyhow!(ROLE_UNAVAILABLE))
    })?;
    let view = read_files_home_view_at(bootstrap_path).map_err(|error| exit(anyhow!(error)))?;
    let mut notices = Vec::new();
    let personal = ensure_personal_project(client, &view, &mut notices);
    notices.iter().for_each(log_notice);
    identity(personal)?;
    let machine = read_machine_id_from_home(home)
        .map_err(anyhow::Error::from)
        .and_then(|text| Ok(Uuid::parse_str(text.trim())?))
        .map_err(|error| exit(error.context("this machine's id is unreadable")))?;
    let owner = identity(require_sole_user(client))?;
    identity(upsert_machine_seen(client, machine, owner))?;
    match adopt_local_api_key(client, &machine.to_string(), bootstrap_path) {
        Ok(AdoptionOutcome::Settled) => {}
        Ok(AdoptionOutcome::LegacySkipped(skip)) => {
            tracing::warn!(target: "gobby.lifecycle", "{skip}");
        }
        Err(error) => warn_adoption_failure(error),
    }
    let session = identity(ensure_system_session(client, machine))?;
    session.iter().for_each(log_notice);
    Ok(())
}

/// Warns a failed key adoption once, after the failed readback that left a minted key live; a
/// driver error is rendered by [`render_error`].
fn warn_adoption_failure(error: AdoptionError) {
    if let Some(readback) = error.readback_failure() {
        tracing::warn!(target: "gobby.lifecycle", "{readback}");
    }
    let error = DriverFailure::redact(error.into());
    tracing::warn!(target: "gobby.lifecycle", "Local API key adoption failed: {error}");
}

/// Logs one identity step's line once through the startup logger, at Python's level.
fn log_notice(notice: &IdentityNotice) {
    let text = &notice.text;
    match notice.level {
        NoticeLevel::Debug => tracing::debug!(target: "gobby.lifecycle", "{text}"),
        NoticeLevel::Info => tracing::info!(target: "gobby.lifecycle", "{text}"),
        NoticeLevel::Warn => tracing::warn!(target: "gobby.lifecycle", "{text}"),
    }
}

/// One identity step's result, with any end of the hub step as its error.
fn identity<T>(result: Result<T, IdentityError>) -> Result<T, HubOutcome<(), HubRefusal>> {
    match identity_outcome(result) {
        HubOutcome::Ready(value) => Ok(value),
        HubOutcome::Refused(refusal) => Err(HubOutcome::Refused(refusal)),
        HubOutcome::Exit(error) => Err(HubOutcome::Exit(error)),
    }
}

/// `SET ROLE` on `client`, then proves `current_user` is that role.
fn take_runtime_role(client: &mut postgres::Client, role: &str) -> Result<()> {
    let quoted = role.replace('"', "\"\"");
    client.batch_execute(&format!("SET ROLE \"{quoted}\""))?;
    let current: String = client
        .query_one("SELECT current_user::text", &[])?
        .try_get(0)
        .map_err(|error| anyhow!("PostgreSQL current user is not text: {error}"))?;
    anyhow::ensure!(
        current == role,
        "PostgreSQL current user is not the runtime role"
    );
    Ok(())
}

/// One attempt of the hub step: connect, the ahead check, apply, verify.
pub trait HubConnector: Send + Sync + 'static {
    type Client: Send + 'static;

    fn connect_and_apply(&self) -> Result<Self::Client, ConnectError>;
}

/// The production connector, on gobby-core's read-write client.
pub struct PgHubConnector {
    database_url: String,
    diagnostics: Option<super::diagnostics::StartupDiagnostics>,
}

impl PgHubConnector {
    pub fn new(database_url: String) -> Self {
        Self {
            database_url,
            diagnostics: None,
        }
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn with_startup_diagnostics(
        mut self,
        diagnostics: super::diagnostics::StartupDiagnostics,
    ) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    pub(super) fn connect(&self) -> anyhow::Result<postgres::Client> {
        match &self.diagnostics {
            Some(diagnostics) => diagnostics.connect_postgres(&self.database_url),
            None => connect_readwrite_without_grant(&self.database_url),
        }
    }

    /// The bootstrap database URL this connector logs in with.
    pub fn database_url(&self) -> &str {
        &self.database_url
    }
}

impl HubConnector for PgHubConnector {
    type Client = postgres::Client;

    fn connect_and_apply(&self) -> Result<Self::Client, ConnectError> {
        // Python's plain login uses the bootstrap URL's credentials and nothing else.
        let mut client = self.connect().map_err(connect_failure)?;
        let schema = client
            .query_one("SELECT current_schema()", &[])
            .map_err(|error| apply_failure(SchemaError::Postgres(error)))?
            .try_get::<_, Option<String>>(0)
            .map_err(|error| {
                ConnectError::Exit(anyhow!("PostgreSQL current schema is not text: {error}"))
            })?
            .ok_or_else(|| {
                ConnectError::Exit(anyhow!("PostgreSQL connection has no current schema"))
            })?;
        let mut runner = SchemaRunner::new(&mut client, &schema).map_err(apply_failure)?;
        // A hub at or above the embedded head owes no migration, so it is verified before
        // apply, which would refuse a hub ahead as an apply-time error.
        let embedded_version = SchemaIdentityContract::embedded().latest_version;
        if runner.current_version().map_err(apply_failure)? >= embedded_version {
            verify_database_identity(&mut runner, false).map_err(|e| verify_disposition(&e))?;
        }
        runner.apply().map_err(apply_failure)?;
        verify_database_identity(&mut runner, false).map_err(|e| verify_disposition(&e))?;
        Ok(client)
    }
}

/// A driver error's class for the retry loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    Transient,
    Credential,
    Other,
}

/// Classifies a driver error by its SQLSTATE and whether the connection closed: the codes
/// `transient_schema_failure` retries are transient, and class 28 is a credential refusal.
pub fn classify(code: Option<&SqlState>, closed: bool) -> ErrorClass {
    let Some(code) = code.map(SqlState::code) else {
        return ErrorClass::Transient;
    };
    if closed {
        return ErrorClass::Transient;
    }
    if code.starts_with("28") {
        ErrorClass::Credential
    } else if code.starts_with("08") || matches!(code, "57P01" | "57P02" | "57P03") {
        ErrorClass::Transient
    } else {
        ErrorClass::Other
    }
}

/// Classifies an apply error. Only a driver error can be anything but an exit.
pub fn apply_error_class(error: &SchemaError) -> ErrorClass {
    match error {
        SchemaError::Postgres(error) => classify(error.code(), error.is_closed()),
        SchemaError::InvalidSchema(_)
        | SchemaError::UnterminatedSql(_)
        | SchemaError::Unsupported(_)
        | SchemaError::ApplyLock(_)
        | SchemaError::Migration { .. }
        | SchemaError::Verification(_)
        | SchemaError::Json(_) => ErrorClass::Other,
    }
}

/// Maps an error from [`verify_database_identity`] to how the attempt ends. A [`VerifyRefusal`]
/// is a refusal, matched by type. A driver error anywhere in the chain is classed by
/// [`classify`] as an apply error is: an unavailable hub (a connection lost mid-verify) is
/// retried, and a class 28 refusal is an admission failure. Any other error is an exit, so only
/// a real schema mismatch is a sticky refusal.
pub fn verify_disposition(error: &anyhow::Error) -> ConnectError {
    if let Some(refusal) = error.downcast_ref::<VerifyRefusal>() {
        return ConnectError::Refused(refusal.clone());
    }
    let driver = error
        .chain()
        .find_map(|source| match source.downcast_ref::<SchemaError>() {
            Some(SchemaError::Postgres(driver)) => Some(driver),
            _ => source.downcast_ref::<postgres::Error>(),
        });
    match driver.map(|driver| (classify(driver.code(), driver.is_closed()), driver)) {
        Some((ErrorClass::Transient, _)) => ConnectError::Transient(render_error(error)),
        Some((ErrorClass::Credential, driver)) => {
            ConnectError::Admission(credential_class(driver.code()))
        }
        _ => ConnectError::Exit(anyhow!(render_error(error))),
    }
}

/// The context a driver error that sits at the top of its chain is rendered under.
const DRIVER_ERROR_CONTEXT: &str = "PostgreSQL request failed";

/// The one rendering of an error at the startup boundary. With a driver error in its chain it is
/// the context text above that error plus [`driver_error_class`], and never the server's message,
/// detail or hint. Any other error keeps its whole chain.
pub fn render_error(error: &anyhow::Error) -> String {
    driver_error_text(error).unwrap_or_else(|| format!("{error:#}"))
}

/// The context text above the first driver-bearing layer of `error`'s chain, then that driver
/// error's class; `None` when no layer holds a driver error. A driver-bearing layer's own text
/// is never used: a transparent [`SchemaError::Postgres`] prints the server's text, and a
/// [`SchemaError::Migration`] carries it in its detail, so a migration is named by its version
/// and file only.
fn driver_error_text(error: &anyhow::Error) -> Option<String> {
    let mut parts = Vec::new();
    for layer in error.chain() {
        if let Some(failure) = layer.downcast_ref::<DriverFailure>() {
            parts.push(failure.text.clone());
            return Some(parts.join(": "));
        }
        let driver = match layer.downcast_ref::<SchemaError>() {
            Some(SchemaError::Postgres(driver)) => Some(driver),
            Some(SchemaError::Migration {
                version,
                filename,
                source,
                ..
            }) => {
                parts.push(format!("schema migration v{version} ({filename}) failed"));
                Some(source)
            }
            Some(_) => None,
            None => layer.downcast_ref::<postgres::Error>(),
        };
        if let Some(driver) = driver {
            if parts.is_empty() {
                parts.push(DRIVER_ERROR_CONTEXT.to_owned());
            }
            parts.push(driver_error_class(driver));
            return Some(parts.join(": "));
        }
        parts.push(layer.to_string());
    }
    None
}

/// A driver error's safe class: `SQLSTATE <code>` when the server reported a well-formed code,
/// otherwise a fixed text for the error kind: `closed connection` when the connection closed,
/// `timeout` for an I/O cause of kind `TimedOut`, `I/O error` for any other I/O cause, and
/// `other driver error` when the driver error has no I/O cause.
fn driver_error_class(driver: &postgres::Error) -> String {
    let code = driver.code().map(SqlState::code).filter(|code| {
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

/// An error whose chain holds a driver error, for output: it reads as [`render_error`]'s text,
/// and the original error stays typed behind [`DriverFailure::cause`] for classification. The
/// cause is not a `source`, so no chain or `Debug` rendering reaches the server's text.
pub struct DriverFailure {
    text: String,
    cause: anyhow::Error,
}

impl DriverFailure {
    /// `error` as a [`DriverFailure`] when its chain holds a driver error, otherwise unchanged.
    pub fn redact(error: anyhow::Error) -> anyhow::Error {
        match driver_error_text(&error) {
            Some(text) => Self { text, cause: error }.into(),
            None => error,
        }
    }

    /// The original error, typed, for classification only.
    pub fn cause(&self) -> &anyhow::Error {
        &self.cause
    }
}

impl std::fmt::Display for DriverFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.text)
    }
}

impl std::fmt::Debug for DriverFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.text)
    }
}

impl std::error::Error for DriverFailure {}

/// Psycopg's class name for a class 28 SQLSTATE a statement reports after the connection is up,
/// the only error text the admission line names.
fn credential_class(code: Option<&SqlState>) -> String {
    match code {
        Some(code) if *code == SqlState::INVALID_PASSWORD => "InvalidPassword",
        _ => "InvalidAuthorizationSpecification",
    }
    .to_owned()
}

/// Psycopg's class for a database URL it refuses before any network I/O.
const MALFORMED_URL_CLASS: &str = "ProgrammingError";

/// Psycopg's class for every refusal the server reports while a connection starts, and for a TLS
/// setup that fails before any is sent: its connect raises `OperationalError` whatever the
/// SQLSTATE, so a wrong password and a missing database both name it.
const CONNECT_REFUSAL_CLASS: &str = "OperationalError";

/// A failed connect. Python's plain login, run before its retrying pool, exits with its admission
/// line on any psycopg error, and the hub step does the same for every failure but an unavailable
/// hub. A URL that does not parse ends the step at once with `ProgrammingError`. A TLS connector
/// that cannot be built, and any refusal the server reports with a SQLSTATE that [`classify`]
/// does not call transient (a credential refusal, a missing database, a role at its connection
/// limit), end it at once with `OperationalError`. Only an unavailable hub is retried, where
/// Python's plain login exits: a driver error with no SQLSTATE or a closed connection, class 08,
/// 57P01 to 57P03, and any other error with no driver error in its chain (a timed-out connect).
fn connect_failure(error: anyhow::Error) -> ConnectError {
    if error.downcast_ref::<InvalidDatabaseUrl>().is_some() {
        return ConnectError::Admission(MALFORMED_URL_CLASS.to_owned());
    }
    if error.downcast_ref::<TlsConnectorUnavailable>().is_some() {
        return ConnectError::Admission(CONNECT_REFUSAL_CLASS.to_owned());
    }
    let driver = error
        .chain()
        .find_map(|source| source.downcast_ref::<postgres::Error>());
    match driver.map(|driver| classify(driver.code(), driver.is_closed())) {
        Some(ErrorClass::Credential | ErrorClass::Other) => {
            ConnectError::Admission(CONNECT_REFUSAL_CLASS.to_owned())
        }
        _ => ConnectError::Transient(render_error(&error)),
    }
}

/// A failed schema read or apply, by [`apply_error_class`]: an unavailable hub is retried, a
/// class 28 refusal is an admission failure, and anything else is an exit.
fn apply_failure(error: SchemaError) -> ConnectError {
    let class = apply_error_class(&error);
    if let (ErrorClass::Credential, SchemaError::Postgres(driver)) = (class, &error) {
        return ConnectError::Admission(credential_class(driver.code()));
    }
    let error = anyhow::Error::from(error);
    match class {
        ErrorClass::Transient => ConnectError::Transient(render_error(&error)),
        _ => ConnectError::Exit(DriverFailure::redact(error)),
    }
}

/// Python's admission line for a login that can never succeed (runner_init/helpers.py:95-100):
/// the error's class, and no DSN or password material.
fn admission_line(class: &str) -> String {
    format!(
        "PostgreSQL hub admission failed ({class}); credentials were not modified. \
         If a password rotation was interrupted, resume it with \
         `gobby datastores rotate-password postgres`."
    )
}

/// Runs `connector` until it is ready, refused or past the last delay. Each attempt runs on a
/// blocking thread; an unavailable hub is retried after each of `delays` in turn.
pub async fn connect_with_retry<C: HubConnector>(
    connector: Arc<C>,
    delays: &[Duration],
) -> HubOutcome<C::Client> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let worker = Arc::clone(&connector);
        let result = match tokio::task::spawn_blocking(move || worker.connect_and_apply()).await {
            Ok(result) => result,
            Err(error) => return HubOutcome::Exit(anyhow!("hub step attempt failed: {error}")),
        };
        let text = match result {
            Ok(client) => return HubOutcome::Ready(client),
            Err(ConnectError::Refused(refusal)) => return HubOutcome::Refused(refusal),
            Err(ConnectError::Exit(error)) => return HubOutcome::Exit(error),
            Err(ConnectError::Admission(class)) => {
                let line = admission_line(&class);
                tracing::error!(target: "gobby.lifecycle", "{line}");
                return HubOutcome::Exit(anyhow!(line));
            }
            Err(ConnectError::Transient(text)) => text,
        };
        let Some(delay) = delays.get(attempt - 1) else {
            return HubOutcome::Exit(anyhow!(
                "PostgreSQL hub unavailable during startup after {attempt} attempts: {text}"
            ));
        };
        tracing::warn!(
            target: "gobby.lifecycle",
            "PostgreSQL hub unavailable during startup (attempt {attempt}); retrying in {:.2}s: {text}",
            delay.as_secs_f64()
        );
        tokio::time::sleep(*delay).await;
    }
}

/// Whether `gdaemon schema verify` failed for a reason a later start can clear (exit 75).
pub fn transient_schema_failure(error: &anyhow::Error) -> bool {
    if let Some(failure) = error.downcast_ref::<DriverFailure>() {
        return transient_schema_failure(failure.cause());
    }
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
/// A driver error stays the typed [`SchemaError`] cause of the returned error, so
/// [`verify_disposition`] can class it.
pub fn verify_database_identity(
    runner: &mut SchemaRunner<'_>,
    allow_uninitialized: bool,
) -> Result<Option<VerificationReport>> {
    let database_version = runner
        .current_version()
        .context("schema verify could not read the database schema version")?;
    // Pytest sweeps a fresh isolated database before applying its first worker schema.
    // With no receipts there is no database identity yet, so only sweeping may proceed.
    if allow_uninitialized && database_version == 0 {
        return Ok(None);
    }
    let embedded_version = SchemaIdentityContract::embedded().latest_version;
    if database_version != embedded_version {
        return Err(logged(VerifyRefusal::version_mismatch(format!(
            "binary-embedded schema identity v{embedded_version} does not match database schema v{database_version}"
        ))));
    }
    runner.verify().map(Some).map_err(|error| match error {
        SchemaError::Postgres(_) => anyhow::Error::from(error).context(format!(
            "schema verify could not read database schema v{database_version}"
        )),
        _ => logged(VerifyRefusal::drift(format!(
            "binary-embedded schema identity v{embedded_version} does not match database schema v{database_version}: {error}"
        ))),
    })
}

/// The environment variable the schema CLI reads its database URL from first.
///
/// It and [`resolve_database_url`] live here, beside the hub's schema identity check, and not
/// in `main.rs` where the schema CLI once kept them: the test-schema sweep's CLI entry is in the
/// library, and the library cannot import from the binary root.
pub const DATABASE_URL_ENV: &str = "GOBBY_DATABASE_URL";

/// Resolves the schema CLI's database URL: [`DATABASE_URL_ENV`], else `bootstrap.yaml`.
pub fn resolve_database_url() -> Result<String> {
    if let Some(database_url) = std::env::var_os(DATABASE_URL_ENV) {
        let database_url = database_url
            .into_string()
            .map_err(|_| anyhow!("{DATABASE_URL_ENV} must be valid UTF-8"))?;
        if !database_url.trim().is_empty() {
            return Ok(database_url);
        }
    }
    let path = bootstrap_path().context("cannot resolve Gobby bootstrap path")?;
    postgres_database_url_from_bootstrap_file(&path)?
        .context("database_url is missing from bootstrap.yaml")
}

/// Logs a refusal's detail, the only place its versions and drift appear.
/// Before routing activates, the schema commands print it verbatim to stderr.
fn logged(refusal: VerifyRefusal) -> anyhow::Error {
    tracing::error!(target: "gobby.lifecycle", "{}", refusal.detail());
    refusal.into()
}

#[cfg(test)]
mod tests;
