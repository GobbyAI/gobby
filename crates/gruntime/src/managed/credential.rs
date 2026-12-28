//! Managed-execution database credentials: Python's `ManagedCredentialManager`
//! (src/gobby/storage/managed_credentials.py) over the auth-schema SQL functions (D19). Every
//! hub write is one of those functions; no table is written directly.
//!
//! Errors and logs name the failing step only, never a password, a DSN or a hub error's text
//! (a role-creating function's error context can quote its statement).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gobby_core::postgres_pool::{Pool, PoolError, TransactionError, quote_identifier};
use gobby_core::schema::auth_schema_for;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Row};
use uuid::Uuid;

use super::bootstrap::{
    Bootstrap, delete_bootstrap, delete_retry_record, materialize_bootstrap, require_private_files,
    write_retry_record,
};
use super::launch::resolve;
use super::rotation::{GRANT_FILE, RotationContext, rewrite_launch_grant};
use crate::conninfo::Conninfo;
use crate::handshake::random_password;

/// `MAX_ROLE_LIFETIME` (storage/managed_credential_types.py:62).
const MAX_ROLE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
/// `REVOCATION_DRAIN_TIMEOUT_SECONDS` and `REVOCATION_POLL_SECONDS` (:64-65).
const REVOCATION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const REVOCATION_POLL: Duration = Duration::from_millis(50);
const OPERATOR_FORCED: &str = "operator-forced";
const ISSUANCE_ROLLBACK: &str = "issuance-rollback";
/// The `failure_code` of an incomplete revocation whose SQL answered -1.
const ACTIVE_SESSIONS_REMAINING: &str = "active_sessions_remaining";

/// Python's `CredentialIssuanceError`, `CredentialAuthorizationError` and the `ValueError`s the
/// manager raises before any hub call. The variants carry no value from the hub or a DSN.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// A scoped role could not be issued and materialized safely.
    #[error("managed credential issuance failed")]
    Issuance,
    /// The hub refused the principal binding (`23505` or `42501`).
    #[error("managed execution access is not authorized")]
    Authorization,
    /// A request the manager refuses before any hub call.
    #[error("{0}")]
    InvalidRequest(&'static str),
    /// `Issuance` caused by a hub pool outage: Python's `CredentialIssuanceError` raised from
    /// the outage (managed_credentials.py:222), or the driver's outage error where Python lets
    /// it escape. The outage is the source, so [`is_pool_unavailable`] finds it.
    #[error("managed credential issuance failed")]
    IssuanceOutage(#[source] HubOutage),
}

/// A hub pool outage, as Python's `is_pool_unavailable` reads one. It carries nothing from the
/// hub, and stands as the source of the error the outage caused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the hub pool is unavailable")]
pub struct HubOutage;

/// The SQLSTATEs outside classes 08, 40 and 53 that Python reads as an outage.
const OUTAGE_SQLSTATES: [&str; 4] = ["57P01", "57P02", "57P03", "57P05"];

/// The kinds of a SQLSTATE-less driver error that mean the connection is gone, as
/// tokio-postgres renders them. They stand for Python's connection-outage messages.
const CONNECTION_LOST: [&str; 4] = [
    "connection closed",
    "error communicating with the server",
    "error connecting to server",
    "timeout waiting for server",
];

/// Python's `is_pool_unavailable` (storage/hub/postgres_pool.py:114-142): `error` or any error in
/// its source chain is a hub outage. A checkout the pool cannot serve is psycopg_pool's
/// `PoolTimeout`, whether every slot is busy, the hub refuses connections or the session hook
/// fails, since psycopg_pool discards a connection whose `configure` raises and keeps waiting;
/// a closed pool is `PoolClosed`, which is not an outage. A driver error is an outage by its
/// SQLSTATE class (08, 40, 53, and the shutdown and idle-session codes), or, without one, when
/// the connection is gone.
pub fn is_pool_unavailable(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |error| error.source()).any(|error| {
        error.is::<HubOutage>()
            || error.downcast_ref::<PoolError>().is_some_and(pool_outage)
            || error
                .downcast_ref::<tokio_postgres::Error>()
                .is_some_and(query_outage)
    })
}

fn pool_outage(error: &PoolError) -> bool {
    matches!(
        error,
        PoolError::AcquireTimeout
            | PoolError::Unavailable { .. }
            | PoolError::RuntimeRoleUnavailable { .. }
    )
}

fn query_outage(error: &tokio_postgres::Error) -> bool {
    match error.code() {
        Some(state) => {
            let code = state.code();
            code.starts_with("08")
                || code.starts_with("40")
                || code.starts_with("53")
                || OUTAGE_SQLSTATES.contains(&code)
        }
        None => {
            let text = error.to_string();
            error.is_closed() || CONNECTION_LOST.iter().any(|kind| text.starts_with(kind))
        }
    }
}

/// `Issuance`, or `IssuanceOutage` when `error` is a hub outage.
pub(super) fn issuance(error: &(dyn std::error::Error + 'static)) -> CredentialError {
    if is_pool_unavailable(error) {
        CredentialError::IssuanceOutage(HubOutage)
    } else {
        CredentialError::Issuance
    }
}

/// The managed owner kinds `issue` accepts (`issue_principal` and `issue_tool_principal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    AgentRun,
    ToolChat,
}

/// Python's `ManagedCredential`: secret-free identity and lifecycle metadata for a scoped role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedCredential {
    pub managed_execution_id: Uuid,
    pub role_name: String,
    pub credential_generation: i32,
    pub issued_at: SystemTime,
    pub expires_at: SystemTime,
    pub bootstrap_path: PathBuf,
}

impl ManagedCredential {
    /// Read this generation's scoped URL for signed grant presentation.
    pub fn scoped_database_url(&self) -> Option<String> {
        let payload: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&self.bootstrap_path).ok()?).ok()?;
        payload["database_url"].as_str().map(str::to_owned)
    }
}

/// Python's `MaintenanceCredential`: the maintenance role and the DSN its grant carries. The DSN
/// holds the role password, so the type has no `Debug`.
pub struct MaintenanceCredential {
    pub credential: ManagedCredential,
    dsn: String,
}

impl MaintenanceCredential {
    pub fn dsn(&self) -> &str {
        &self.dsn
    }
}

/// Python's `RevocationOutcome`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevocationOutcome {
    pub completed: bool,
    pub revoked_count: i32,
    pub retry_recorded: bool,
    pub failure_code: Option<String>,
}

/// The arguments of Python's `ManagedCredentialManager.issue`.
#[derive(Debug, Clone, Copy)]
pub struct IssueRequest<'a> {
    pub managed_execution_id: Uuid,
    pub owner_kind: OwnerKind,
    pub session_id: Uuid,
    pub agent_run_id: Option<Uuid>,
    pub expires_at: SystemTime,
    pub requested_project_path: Option<&'a str>,
}

/// The arguments of Python's `ManagedCredentialManager.issue_maintenance`.
#[derive(Debug, Clone, Copy)]
pub struct MaintenanceRequest {
    pub managed_execution_id: Uuid,
    pub project_id: Uuid,
    pub expires_at: SystemTime,
    pub code_overlay_project_id: Option<Uuid>,
}

/// Why a step inside issuance's `try` failed: a hub outage, the hub's SQLSTATE when it refused,
/// else nothing. It never holds the hub error, whose context can quote a statement.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Outage,
    Hub(Option<SqlState>),
    Issuance,
}

impl Failure {
    /// The failure where Python lets it escape, or wraps it in `CredentialIssuanceError`.
    pub(super) fn into_issuance(self) -> CredentialError {
        match self {
            Self::Outage => CredentialError::IssuanceOutage(HubOutage),
            Self::Hub(_) | Self::Issuance => CredentialError::Issuance,
        }
    }
}

impl From<tokio_postgres::Error> for Failure {
    fn from(error: tokio_postgres::Error) -> Self {
        if query_outage(&error) {
            Self::Outage
        } else {
            Self::Hub(error.code().cloned())
        }
    }
}

impl From<PoolError> for Failure {
    fn from(error: PoolError) -> Self {
        if is_pool_unavailable(&error) {
            Self::Outage
        } else {
            Self::Issuance
        }
    }
}

impl From<TransactionError> for Failure {
    fn from(error: TransactionError) -> Self {
        match error {
            TransactionError::Pool(error) => error.into(),
            TransactionError::Server(error) | TransactionError::IndeterminateCommit(error) => {
                error.into()
            }
            _ => Self::Issuance,
        }
    }
}

pub(super) fn hub(error: tokio_postgres::Error) -> Failure {
    Failure::from(error)
}

/// `issue`'s `except` arm (managed_credentials.py:205-222): the hub's `23505` and `42501` refuse
/// as `Authorization`; anything else is `CredentialIssuanceError` raised from the failure.
pub(super) fn issue_refusal(failure: Failure) -> CredentialError {
    match failure {
        Failure::Hub(Some(code))
            if code == SqlState::UNIQUE_VIOLATION || code == SqlState::INSUFFICIENT_PRIVILEGE =>
        {
            CredentialError::Authorization
        }
        failure => failure.into_issuance(),
    }
}

/// Python's `ManagedCredentialManager` for one machine: the hub pool, the hub conninfo the scoped
/// DSNs are built from (Python's `HubDatabase.conninfo`), and the managed runtime root. The
/// fields are shared with the sibling rotation module.
pub struct ManagedCredentials {
    pub(super) pool: Arc<Pool>,
    pub(super) hub_conninfo: String,
    pub(super) machine_id: Uuid,
    pub(super) runtime_root: PathBuf,
    sql_timeout: Option<Duration>,
}

impl ManagedCredentials {
    pub fn new(
        pool: Arc<Pool>,
        hub_conninfo: String,
        machine_id: Uuid,
        runtime_root: PathBuf,
    ) -> Self {
        Self {
            pool,
            hub_conninfo,
            machine_id,
            runtime_root,
            sql_timeout: None,
        }
    }

    pub fn with_sql_timeout(mut self, timeout: Duration) -> Self {
        self.sql_timeout = Some(timeout);
        self
    }

    /// `issue` (managed_credentials.py:131-224): the expiry check and the heartbeat, then
    /// `issue_principal` (agent_run, with `realpath(normpath(path))`) or `issue_tool_principal`
    /// (tool_chat, the path as given), the scoped DSN and the bootstrap. Any failure after the
    /// role exists revokes that generation (`issuance-rollback`). The hub's `23505` and `42501`
    /// refuse as `Authorization`; every other failure is `Issuance`.
    ///
    /// No launch-grant rewriter is bound, so a later generation over a `grant.json` refuses.
    pub async fn issue(
        &self,
        request: IssueRequest<'_>,
    ) -> Result<ManagedCredential, CredentialError> {
        self.issue_rewriting(request, None).await
    }

    /// Mint a ToolChat credential only while the session belongs to the admitted project.
    pub async fn issue_tool_chat_for_project(
        &self,
        request: IssueRequest<'_>,
        project: Uuid,
    ) -> Result<ManagedCredential, CredentialError> {
        if !matches!(request.owner_kind, OwnerKind::ToolChat) {
            return Err(CredentialError::Authorization);
        }
        self.issue_attempt_for_project(request, None, Some(project))
            .await?
    }

    /// [`Self::issue`] with Python's bound launch-grant rewriter: a later generation rewrites the
    /// `grant.json` it finds (:198-203).
    pub(super) async fn issue_rewriting(
        &self,
        request: IssueRequest<'_>,
        rewriter: Option<&RotationContext<'_>>,
    ) -> Result<ManagedCredential, CredentialError> {
        self.issue_attempt(request, rewriter).await?
    }

    /// [`Self::issue_rewriting`], with its refusal apart from what Python raises as another
    /// error: the inner error is `CredentialIssuanceError` or `CredentialAuthorizationError`, the
    /// outer one a failed expiry check or heartbeat, or a rollback whose `revoke` raised.
    pub(super) async fn issue_attempt(
        &self,
        request: IssueRequest<'_>,
        rewriter: Option<&RotationContext<'_>>,
    ) -> Result<Result<ManagedCredential, CredentialError>, CredentialError> {
        self.issue_attempt_for_project(request, rewriter, None)
            .await
    }

    async fn issue_attempt_for_project(
        &self,
        request: IssueRequest<'_>,
        rewriter: Option<&RotationContext<'_>>,
        project: Option<Uuid>,
    ) -> Result<Result<ManagedCredential, CredentialError>, CredentialError> {
        require_private_files()?;
        let issued_at = SystemTime::now();
        let expires_at = validate_expiry(issued_at, request.expires_at)?;
        self.heartbeat().await?;
        let password = random_password();
        let mut minted = None;
        let issued = self
            .issue_minting(
                &request,
                (issued_at, expires_at),
                &password,
                rewriter,
                &mut minted,
                project,
            )
            .await;
        drop(password);
        match issued {
            Ok(Some(credential)) => Ok(Ok(credential)),
            Ok(None) => Ok(Err(CredentialError::Authorization)),
            Err(failure) => {
                self.roll_back(request.managed_execution_id, minted).await?;
                // The bound ToolChat issuer uses 23503 for an unregistered checkout or session.
                if project.is_some()
                    && failure == Failure::Hub(Some(SqlState::FOREIGN_KEY_VIOLATION))
                {
                    return Ok(Err(CredentialError::Authorization));
                }
                Ok(Err(issue_refusal(failure)))
            }
        }
    }

    /// The body of `issue`'s `try`. `minted` names the generation once the role exists.
    async fn issue_minting(
        &self,
        request: &IssueRequest<'_>,
        (issued_at, expires_at): (SystemTime, SystemTime),
        password: &str,
        rewriter: Option<&RotationContext<'_>>,
        minted: &mut Option<i32>,
        project: Option<Uuid>,
    ) -> Result<Option<ManagedCredential>, Failure> {
        let execution = request.managed_execution_id;
        let (role_name, generation) = {
            let auth = self.auth_schema().await?;
            let row = match request.owner_kind {
                OwnerKind::ToolChat => {
                    self.pool
                        .transaction(None, async |tx| {
                            // Keep the admitted project fixed through the issuer's lookup and mint.
                            if let Some(project) = project
                                && tx
                                    .query_opt(
                                        "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 \
                                         AND project_id = $3 FOR SHARE",
                                        &[&request.session_id, &self.machine_id, &project],
                                    )
                                    .await?
                                    .is_none()
                            {
                                return Ok(None);
                            }
                            tx.query_opt(
                                &format!(
                                    "SELECT role_name::text, credential_generation \
                                         FROM {auth}.issue_tool_principal($1, $2, $3, $4, $5, $6)"
                                ),
                                &[
                                    &execution,
                                    &request.session_id,
                                    &self.machine_id,
                                    &expires_at,
                                    &password,
                                    &request.requested_project_path,
                                ],
                            )
                            .await
                        })
                        .await
                }
                OwnerKind::AgentRun => {
                    let project_path = match request.requested_project_path {
                        Some(path) => Some(canonical_path(path).ok_or(Failure::Issuance)?),
                        None => None,
                    };
                    self.write(
                        &format!(
                            "SELECT role_name::text, credential_generation \
                             FROM {auth}.issue_principal($1, $2, $3, $4, $5, $6, $7, $8)"
                        ),
                        &[
                            &execution,
                            &"agent_run",
                            &request.session_id,
                            &request.agent_run_id,
                            &self.machine_id,
                            &expires_at,
                            &password,
                            &project_path,
                        ],
                    )
                    .await
                }
            }?;
            let row = match row {
                Some(row) => row,
                None if project.is_some() => return Ok(None),
                None => return Err(Failure::Issuance),
            };
            let role_name: String = row.try_get(0).map_err(|_| Failure::Issuance)?;
            let generation: i32 = row.try_get(1).map_err(|_| Failure::Issuance)?;
            (role_name, generation)
        };
        *minted = Some(generation);
        let scoped = scoped_dsn(&self.hub_conninfo, &role_name, password, execution)
            .map_err(|_| Failure::Issuance)?;
        let bootstrap_path = materialize_bootstrap(
            &self.runtime_root,
            &Bootstrap {
                managed_execution_id: execution,
                role_name: &role_name,
                credential_generation: generation,
                expires_at,
                scoped_dsn: &scoped,
            },
        )
        .map_err(|_| Failure::Issuance)?;
        let credential = ManagedCredential {
            managed_execution_id: execution,
            role_name,
            credential_generation: generation,
            issued_at,
            expires_at,
            bootstrap_path,
        };
        if generation > 1
            && credential
                .bootstrap_path
                .with_file_name(GRANT_FILE)
                .exists()
        {
            rewrite_launch_grant(&credential, &scoped, rewriter.ok_or(Failure::Issuance)?)
                .await
                .map_err(|()| Failure::Issuance)?;
        }
        Ok(Some(credential))
    }

    /// `issue_maintenance` (:226-288): the expiry check and the heartbeat, then
    /// `issue_maintenance_principal`, the scoped DSN and the bootstrap. Any failure after the
    /// role exists revokes that generation; every failure is `Issuance`.
    pub async fn issue_maintenance(
        &self,
        request: MaintenanceRequest,
    ) -> Result<MaintenanceCredential, CredentialError> {
        require_private_files()?;
        let issued_at = SystemTime::now();
        let expires_at = validate_expiry(issued_at, request.expires_at)?;
        self.heartbeat().await?;
        let password = random_password();
        let mut minted = None;
        let issued = self
            .issue_maintenance_minting(&request, issued_at, expires_at, &password, &mut minted)
            .await;
        drop(password);
        match issued {
            Ok(credential) => Ok(credential),
            Err(failure) => {
                let _ = self.roll_back(request.managed_execution_id, minted).await;
                Err(failure.into_issuance())
            }
        }
    }

    /// The body of `issue_maintenance`'s `try`.
    async fn issue_maintenance_minting(
        &self,
        request: &MaintenanceRequest,
        issued_at: SystemTime,
        expires_at: SystemTime,
        password: &str,
        minted: &mut Option<i32>,
    ) -> Result<MaintenanceCredential, Failure> {
        let execution = request.managed_execution_id;
        let (role_name, generation) = {
            let auth = self.auth_schema().await?;
            let row = self
                .write(
                    &format!(
                        "SELECT role_name::text, credential_generation \
                         FROM {auth}.issue_maintenance_principal($1, $2, $3, $4, $5, $6)"
                    ),
                    &[
                        &execution,
                        &request.project_id,
                        &self.machine_id,
                        &expires_at,
                        &password,
                        &request.code_overlay_project_id,
                    ],
                )
                .await?
                .ok_or(Failure::Issuance)?;
            let role_name: String = row.try_get(0).map_err(|_| Failure::Issuance)?;
            let generation: i32 = row.try_get(1).map_err(|_| Failure::Issuance)?;
            (role_name, generation)
        };
        *minted = Some(generation);
        let dsn = scoped_dsn(&self.hub_conninfo, &role_name, password, execution)
            .map_err(|_| Failure::Issuance)?;
        let bootstrap_path = materialize_bootstrap(
            &self.runtime_root,
            &Bootstrap {
                managed_execution_id: execution,
                role_name: &role_name,
                credential_generation: generation,
                expires_at,
                scoped_dsn: &dsn,
            },
        )
        .map_err(|_| Failure::Issuance)?;
        Ok(MaintenanceCredential {
            credential: ManagedCredential {
                managed_execution_id: execution,
                role_name,
                credential_generation: generation,
                issued_at,
                expires_at,
                bootstrap_path,
            },
            dsn,
        })
    }

    /// The `except` arm's revoke of a generation that was issued. An incomplete revocation is
    /// not an error; one that raises is.
    async fn roll_back(
        &self,
        managed_execution_id: Uuid,
        minted: Option<i32>,
    ) -> Result<(), CredentialError> {
        if let Some(generation) = minted {
            self.revoke(managed_execution_id, Some(generation), ISSUANCE_ROLLBACK)
                .await?;
        }
        Ok(())
    }

    /// `revoke` (:299-350): `revoke_principal(execution, generation)`, or
    /// `force_revoke_principal(execution)` for the `operator-forced` reason, which refuses a
    /// generation. While the SQL answers -1 (sessions still open) it is polled every 50 ms for up
    /// to 5 s. A -1 or a hub failure leaves an incomplete outcome: the matching bootstrap is
    /// deleted and `revocation-retry.json` records the attempt. A completed revoke deletes the
    /// matching bootstrap and the retry record.
    ///
    /// `failure_code` is Python's exception class name, which has no Rust counterpart: a hub
    /// refusal with a SQLSTATE reads `DatabaseError`, a failure without one (the pool, the
    /// connection, a row that does not decode) `OperationalError`. A -1 reads
    /// `active_sessions_remaining`, as in Python.
    pub async fn revoke(
        &self,
        managed_execution_id: Uuid,
        generation: Option<i32>,
        reason: &str,
    ) -> Result<RevocationOutcome, CredentialError> {
        let forced = reason == OPERATOR_FORCED;
        if forced && generation.is_some() {
            return Err(CredentialError::InvalidRequest(
                "operator-forced revocation cannot specify a generation",
            ));
        }
        let (revoked_count, failure) = match self
            .revoked_count(managed_execution_id, generation, forced)
            .await
        {
            Ok(count) => (count, None),
            Err(code) => (-1, Some(code)),
        };
        if revoked_count < 0 {
            let failure_code = failure.unwrap_or(ACTIVE_SESSIONS_REMAINING);
            delete_bootstrap(&self.runtime_root, managed_execution_id, generation)
                .map_err(|_| CredentialError::Issuance)?;
            write_retry_record(
                &self.runtime_root,
                managed_execution_id,
                generation,
                reason,
                failure_code,
            )
            .map_err(|_| {
                if cfg!(unix) {
                    CredentialError::Issuance
                } else {
                    CredentialError::InvalidRequest(
                        "managed credential revocation retry records are unsupported on this platform",
                    )
                }
            })?;
            return Ok(RevocationOutcome {
                completed: false,
                revoked_count: 0,
                retry_recorded: true,
                failure_code: Some(failure_code.to_owned()),
            });
        }
        delete_bootstrap(&self.runtime_root, managed_execution_id, generation)
            .map_err(|_| CredentialError::Issuance)?;
        delete_retry_record(&self.runtime_root, managed_execution_id)
            .map_err(|_| CredentialError::Issuance)?;
        Ok(RevocationOutcome {
            completed: true,
            revoked_count,
            ..RevocationOutcome::default()
        })
    }

    /// The SQL loop of `revoke`'s `try`: the revoked count, or the failure code.
    async fn revoked_count(
        &self,
        managed_execution_id: Uuid,
        generation: Option<i32>,
        forced: bool,
    ) -> Result<i32, &'static str> {
        const DATABASE_ERROR: &str = "DatabaseError";
        const OPERATIONAL_ERROR: &str = "OperationalError";
        let code = |error: TransactionError| match error {
            TransactionError::Server(error) | TransactionError::IndeterminateCommit(error)
                if error.code().is_some() =>
            {
                DATABASE_ERROR
            }
            _ => OPERATIONAL_ERROR,
        };
        let deadline = Instant::now() + REVOCATION_DRAIN_TIMEOUT;
        let auth = self.auth_schema().await.map_err(|failure| match failure {
            Failure::Hub(Some(_)) => DATABASE_ERROR,
            _ => OPERATIONAL_ERROR,
        })?;
        loop {
            let row = if forced {
                self.write(
                    &format!("SELECT {auth}.force_revoke_principal($1)"),
                    &[&managed_execution_id],
                )
                .await
            } else {
                self.write(
                    &format!("SELECT {auth}.revoke_principal($1, $2)"),
                    &[&managed_execution_id, &generation],
                )
                .await
            }
            .map_err(code)?
            .ok_or(OPERATIONAL_ERROR)?;
            let count: i32 = row.try_get(0).map_err(|_| OPERATIONAL_ERROR)?;
            if count >= 0 || Instant::now() >= deadline {
                return Ok(count);
            }
            tokio::time::sleep(REVOCATION_POLL).await;
        }
    }

    /// `force_revoke` (:290-291): `revoke(execution, reason="operator-forced")`.
    pub async fn force_revoke(
        &self,
        managed_execution_id: Uuid,
    ) -> Result<RevocationOutcome, CredentialError> {
        self.revoke(managed_execution_id, None, OPERATOR_FORCED)
            .await
    }

    /// `release_forced_revocation` (:293-297): true when a forced revocation was deleted.
    pub async fn release_forced_revocation(
        &self,
        managed_execution_id: Uuid,
    ) -> Result<bool, CredentialError> {
        let auth = self.auth_schema().await.map_err(Failure::into_issuance)?;
        let row = self
            .write(
                &format!("SELECT {auth}.release_forced_revocation($1)"),
                &[&managed_execution_id],
            )
            .await
            .map_err(|error| Failure::from(error).into_issuance())?
            .ok_or(CredentialError::Issuance)?;
        let released: Option<bool> = row.try_get(0).map_err(|_| CredentialError::Issuance)?;
        Ok(released.unwrap_or(false))
    }

    /// `get_live_binding_generation` (:412-431): the generation of the one binding of this
    /// machine's `managed_binding_states` for the execution with neither a revocation request nor
    /// a drain deadline, or `None` unless exactly one exists.
    pub async fn live_binding_generation(
        &self,
        managed_execution_id: Uuid,
    ) -> Result<Option<i32>, CredentialError> {
        let client = self.pool.get().await.map_err(|error| issuance(&error))?;
        let auth = auth_schema(&client).await.map_err(Failure::into_issuance)?;
        let rows = client
            .query(
                &format!(
                    "SELECT managed_execution_id, credential_generation, \
                     revocation_requested_at IS NULL AND predecessor_drain_deadline IS NULL \
                     FROM {auth}.managed_binding_states($1)"
                ),
                &[&self.machine_id],
            )
            .await
            .map_err(|error| issuance(&error))?;
        let mut candidates = Vec::new();
        for row in &rows {
            let execution: Uuid = row.try_get(0).map_err(|_| CredentialError::Issuance)?;
            let current: bool = row.try_get(2).map_err(|_| CredentialError::Issuance)?;
            if execution == managed_execution_id && current {
                candidates.push(row);
            }
        }
        match candidates.as_slice() {
            [row] => Ok(Some(row.try_get(1).map_err(|_| CredentialError::Issuance)?)),
            _ => Ok(None),
        }
    }

    /// Exact, unrevoked generations of a local agent run, including an incomplete revoke.
    pub async fn outstanding_agent_generations(
        &self,
        run: Uuid,
    ) -> Result<Vec<i32>, CredentialError> {
        let client = self.pool.get().await.map_err(|error| issuance(&error))?;
        let auth = auth_schema(&client).await.map_err(Failure::into_issuance)?;
        let rows = client
            .query(
                &format!(
                    "SELECT credential_generation FROM {auth}.managed_binding_states($1)
                     WHERE managed_execution_id = $2 AND agent_run_id = $2 AND owner_kind = 'agent_run'"
                ),
                &[&self.machine_id, &run],
            )
            .await
            .map_err(|error| issuance(&error))?;
        rows.iter()
            .map(|row| row.try_get(0).map_err(|_| CredentialError::Issuance))
            .collect()
    }

    /// `heartbeat` (:123-128): `heartbeat_daemon(machine, 2 minutes)`.
    pub(super) async fn heartbeat(&self) -> Result<(), CredentialError> {
        let auth = self.auth_schema().await.map_err(Failure::into_issuance)?;
        self.write(
            &format!("SELECT {auth}.heartbeat_daemon($1, interval '2 minutes')"),
            &[&self.machine_id],
        )
        .await
        .map_err(|error| Failure::from(error).into_issuance())?;
        Ok(())
    }

    /// [`auth_schema`] on a checkout of its own, as Python resolves it before its first write.
    pub(super) async fn auth_schema(&self) -> Result<String, Failure> {
        let lookup = async {
            let client = self.pool.get().await?;
            auth_schema(&client).await
        };
        match self.sql_timeout {
            Some(timeout) => tokio::time::timeout(timeout, lookup)
                .await
                .map_err(|_| Failure::Issuance)?,
            None => lookup.await,
        }
    }

    /// One writing statement in a transaction of its own, as Python's `fetchone` commits each.
    /// The pool checks the daemon's lease fence and applies the configured write deadline.
    pub(super) async fn write(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, TransactionError> {
        let write = async |transaction: &gobby_core::postgres_pool::Transaction<'_>| {
            transaction.query_opt(statement, params).await
        };
        if let Some(timeout) = self.sql_timeout {
            self.pool
                .transaction_until(tokio::time::Instant::now() + timeout, None, write)
                .await
        } else {
            self.pool.transaction(None, write).await
        }
    }
}

/// The quoted agent-auth schema serving the pool's hub schema.
pub(super) async fn auth_schema(client: &Client) -> Result<String, Failure> {
    let row = client
        .query_one("SELECT current_schema()::text", &[])
        .await
        .map_err(hub)?;
    let schema: String = row.try_get(0).map_err(|_| Failure::Issuance)?;
    quote_identifier(&auth_schema_for(&schema)).map_err(|_| Failure::Issuance)
}

/// `_validate_expiry` (:834-844): the expiry must be in the future and at most 24 hours out.
pub(super) fn validate_expiry(
    issued_at: SystemTime,
    expires_at: SystemTime,
) -> Result<SystemTime, CredentialError> {
    if expires_at <= issued_at {
        return Err(CredentialError::InvalidRequest(
            "managed credential expiry must be in the future",
        ));
    }
    if expires_at > issued_at + MAX_ROLE_LIFETIME {
        return Err(CredentialError::InvalidRequest(
            "managed credential lifetime exceeds 24 hours",
        ));
    }
    Ok(expires_at)
}

/// `_scoped_dsn` (:846-853): the hub conninfo parsed as `conninfo_to_dict` parses it, with the
/// role, its password and the execution's `application_name` set as `dict.update` sets them, and
/// rendered as `make_conninfo("", **parsed)`.
pub fn scoped_dsn(
    hub_conninfo: &str,
    role_name: &str,
    password: &str,
    managed_execution_id: Uuid,
) -> Result<String, CredentialError> {
    let mut parsed = Conninfo::from_url(hub_conninfo).map_err(|_| CredentialError::Issuance)?;
    parsed.set("user", role_name.to_owned());
    parsed.set("password", password.to_owned());
    parsed.set(
        "application_name",
        format!("gobby-agent-{managed_execution_id}"),
    );
    Ok(parsed.render())
}

/// `_canonical_path` (:76-80): `os.path.realpath(os.path.normpath(path))`. `..` is folded before
/// any symbolic link is followed.
fn canonical_path(path: &str) -> Option<String> {
    if path.contains('\0') {
        return None;
    }
    let resolved = resolve(Path::new(&normpath(path))).ok()?;
    resolved.into_os_string().into_string().ok()
}

/// `posixpath.normpath`: separators collapsed, `.` dropped and `..` folded lexically; two leading
/// slashes are kept, three or more become one; an empty result is `.`.
fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part != ".." || (initial.is_empty() && parts.is_empty()) || parts.last() == Some(&"..") {
            parts.push(part);
        } else {
            parts.pop();
        }
    }
    let joined = format!("{initial}{}", parts.join("/"));
    if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::canonical_path;
    use super::normpath;

    #[test]
    fn normpath_matches_python() {
        // posixpath.normpath(path)
        for (path, expected) in [
            ("", "."),
            ("/", "/"),
            ("//", "//"),
            ("///", "/"),
            ("//a//b/", "//a/b"),
            ("a/./b/../c", "a/c"),
            ("../a/..", ".."),
            ("/../a", "/a"),
            ("a/../..", ".."),
            ("./", "."),
        ] {
            assert_eq!(normpath(path), expected, "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn canonical_path_follows_dangling_links_as_python() {
        // os.path.realpath(os.path.normpath(path)), where `link` names a missing target.
        let home = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(home.path()).expect("real tempdir");
        std::os::unix::fs::symlink("nested/absent", root.join("link")).expect("symlink");
        for (path, expected) in [
            ("link", "nested/absent"),
            ("link/child", "nested/absent/child"),
            // normpath runs first, so `..` drops the link itself.
            ("link/../sibling", "sibling"),
        ] {
            let given = format!("{}/{path}", root.display());
            let expected = format!("{}/{expected}", root.display());
            assert_eq!(canonical_path(&given), Some(expected), "{path}");
        }
    }
}
